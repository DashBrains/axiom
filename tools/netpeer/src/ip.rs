//! The peer's IPv4 side (M20; ADR 0023): it is `10.0.2.2`, answers ARP
//! for that address and ICMP echo requests to it, and checks every IPv4
//! and ARP frame the guest sends.
//!
//! It is also the guest's router (M26; ADR 0030), with one host behind
//! it, [`FAR_IP`] (`192.0.2.80`), which answers ping, DNS, and TCP like
//! the peer (with its own address). The checks that the guest routes:
//! every IPv4 frame goes to the peer's MAC (the router's) unless it is the
//! limited broadcast (`bad ipv4 from the guest: to MAC M`); an on-link
//! address other than the peer's never reaches the router (`bad ipv4 from
//! the guest: on-link A sent to the router`); and the guest never asks
//! ARP for an off-link address (`bad arp from the guest: request for
//! off-link A`). Packets for any other off-link address are dropped, as a
//! router without a route would (`router: nothing at A, dropped`).
//!
//! Echo data starting `axiom:` is a command from the guest's test:
//! - `axiom:malformed`: first send [`malformed`]'s frames, each with one
//!   defect, then the reply;
//! - `axiom:ping-me`: first ask ARP for the guest's address and send it an
//!   echo request (padded to 60 bytes), then the reply;
//! - `axiom:silent`: no reply;
//! - `axiom:quit`: reply, then exit.
//!
//! Log lines the harness checks: `arp request for A from B: replied` (or
//! `: no answer`), `arp reply: A is at M`, `icmp echo request seq N len L:
//! replied` (`icmp echo request to 192.0.2.80 seq N …` for the far host), `icmp echo reply from A seq N len L: ok`, `malformed: N
//! frames`. A guest frame that fails a check logs `bad …`, and a reply to
//! a malformed frame logs `unexpected …`; either fails the case.

use crate::PEER_MAC;

pub const PEER_IP: [u8; 4] = [10, 0, 2, 2];
pub const GUEST_IP: [u8; 4] = [10, 0, 2, 15];
/// The host behind the peer's router (TEST-NET-1, RFC 5737).
pub const FAR_IP: [u8; 4] = [192, 0, 2, 80];
pub const TYPE_IPV4: u16 = 0x0800;
pub const TYPE_ARP: u16 = 0x0806;
/// Echo identifier of the peer's own requests (`ping-me`).
pub const PEER_IDENT: u16 = 0x7e57;
/// Echo identifier of the malformed frames: a reply to one is a failure.
pub const BAD_IDENT: u16 = 0xbad0;
const PING_ME_DATA: &[u8] = b"from the peer";

/// What one guest frame leads to.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Response {
    pub replies: Vec<Vec<u8>>,
    pub lines: Vec<String>,
    pub quit: bool,
    /// A frame of an EtherType the peer does not speak.
    pub other: bool,
}

impl Response {
    pub fn line(text: String) -> Self {
        Self {
            lines: vec![text],
            ..Self::default()
        }
    }
}

/// Whether the peer answers for `address`: itself, or the far host.
pub fn serves(address: &[u8]) -> bool {
    address == PEER_IP || address == FAR_IP
}

/// Whether `address` is on the guest's network, `10.0.2.0/24`.
pub fn on_link(address: &[u8]) -> bool {
    address.get(..3) == Some(&PEER_IP[..3])
}

/// What log lines add for the far host: `" to 192.0.2.80"`; nothing for
/// the peer, so its lines are unchanged.
pub fn to(host: &[u8]) -> String {
    match host == PEER_IP {
        true => String::new(),
        false => format!(" to {}", ip(host)),
    }
}

pub fn ip(address: &[u8]) -> String {
    address
        .iter()
        .map(u8::to_string)
        .collect::<Vec<_>>()
        .join(".")
}

fn mac(address: &[u8]) -> String {
    address
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

pub fn checksum(bytes: &[u8]) -> u16 {
    let mut sum = 0u32;
    for chunk in bytes.chunks(2) {
        let word = match chunk {
            [high, low] => u16::from_be_bytes([*high, *low]),
            [high] => u16::from_be_bytes([*high, 0]),
            _ => 0,
        };
        sum += u32::from(word);
    }
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

pub fn ethernet(destination: [u8; 6], ethertype: u16, payload: &[u8]) -> Vec<u8> {
    let mut out = destination.to_vec();
    out.extend_from_slice(&PEER_MAC);
    out.extend_from_slice(&ethertype.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

pub fn arp(op: u16, sender: ([u8; 6], [u8; 4]), target: ([u8; 6], [u8; 4])) -> Vec<u8> {
    let mut out = vec![0, 1, 8, 0, 6, 4];
    out.extend_from_slice(&op.to_be_bytes());
    out.extend_from_slice(&sender.0);
    out.extend_from_slice(&sender.1);
    out.extend_from_slice(&target.0);
    out.extend_from_slice(&target.1);
    out
}

/// An IPv4 packet with a correct header checksum.
pub fn ipv4(source: [u8; 4], destination: [u8; 4], protocol: u8, payload: &[u8]) -> Vec<u8> {
    let total = (20 + payload.len()) as u16;
    let mut out = vec![0x45, 0];
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(&[0, 1, 0, 0, 64, protocol, 0, 0]);
    out.extend_from_slice(&source);
    out.extend_from_slice(&destination);
    let sum = checksum(&out);
    out[10..12].copy_from_slice(&sum.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

pub fn echo(kind: u8, ident: u16, seq: u16, data: &[u8]) -> Vec<u8> {
    let mut out = vec![kind, 0, 0, 0];
    out.extend_from_slice(&ident.to_be_bytes());
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(data);
    let sum = checksum(&out);
    out[2..4].copy_from_slice(&sum.to_be_bytes());
    out
}

/// Handles one ARP or IPv4 frame from the guest.
pub fn respond(frame: &[u8]) -> Response {
    let guest_mac: [u8; 6] = frame[6..12].try_into().unwrap_or([0; 6]);
    let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
    let payload = &frame[14..];
    match ethertype {
        TYPE_ARP => respond_arp(guest_mac, payload),
        _ => check_link(frame).unwrap_or_else(|| respond_ipv4(guest_mac, payload)),
    }
}

/// An IPv4 frame from the guest goes to the peer's MAC (the only host on
/// the link, and the router), or to the broadcast MAC for the limited
/// broadcast (DHCP); `Some` with the report otherwise.
pub fn check_link(frame: &[u8]) -> Option<Response> {
    let destination = frame.get(..6)?;
    let broadcast = destination == [0xff; 6] && frame.get(30..34) == Some(&[255; 4][..]);
    match destination == PEER_MAC || broadcast {
        true => None,
        false => Some(Response::line(format!(
            "bad ipv4 from the guest: to MAC {}",
            mac(destination)
        ))),
    }
}

/// The router's part, for a checked packet from the guest: `None` for a
/// host the peer serves (or the limited broadcast), otherwise what
/// becomes of it.
pub fn forward(packet: &[u8]) -> Option<Response> {
    let destination = &packet[16..20];
    if serves(destination) || destination == [255; 4] {
        return None;
    }
    Some(Response::line(match on_link(destination) {
        true => format!(
            "bad ipv4 from the guest: on-link {} sent to the router",
            ip(destination)
        ),
        false => format!("router: nothing at {}, dropped", ip(destination)),
    }))
}

fn respond_arp(guest_mac: [u8; 6], payload: &[u8]) -> Response {
    if payload.len() < 28 || payload[..6] != [0, 1, 8, 0, 6, 4] {
        return Response::line(format!("bad arp from the guest: {} bytes", payload.len()));
    }
    let op = u16::from_be_bytes([payload[6], payload[7]]);
    let (sender_mac, sender_ip) = (&payload[8..14], &payload[14..18]);
    let (target_mac, target_ip) = (&payload[18..24], &payload[24..28]);
    if sender_mac != guest_mac || sender_ip != GUEST_IP {
        return Response::line(format!(
            "bad arp from the guest: sender {} at {}",
            ip(sender_ip),
            mac(sender_mac)
        ));
    }
    match op {
        1 if !on_link(target_ip) => Response::line(format!(
            "bad arp from the guest: request for off-link {}",
            ip(target_ip)
        )),
        1 if target_ip == PEER_IP => Response {
            replies: vec![ethernet(
                guest_mac,
                TYPE_ARP,
                &arp(2, (PEER_MAC, PEER_IP), (guest_mac, GUEST_IP)),
            )],
            lines: vec![format!(
                "arp request for {} from {}: replied",
                ip(target_ip),
                ip(sender_ip)
            )],
            ..Response::default()
        },
        1 => Response::line(format!(
            "arp request for {} from {}: no answer",
            ip(target_ip),
            ip(sender_ip)
        )),
        2 if target_ip == PEER_IP && target_mac == PEER_MAC => Response::line(format!(
            "arp reply: {} is at {}",
            ip(sender_ip),
            mac(sender_mac)
        )),
        _ => Response::line(format!("bad arp from the guest: operation {op}")),
    }
}

/// The checks of every IPv4 header from the guest; `Some` with the report
/// if one fails.
pub fn check_header(packet: &[u8]) -> Option<Response> {
    let bad = |what: &str| Some(Response::line(format!("bad ipv4 from the guest: {what}")));
    if packet.len() < 20 || packet[0] != 0x45 {
        return bad("header");
    }
    if checksum(&packet[..20]) != 0 {
        return bad("header checksum");
    }
    let total = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
    if total != packet.len() {
        return bad("total length");
    }
    if packet[6..8] != [0x40, 0] || packet[8] != 64 {
        return bad("flags or ttl");
    }
    None
}

fn respond_ipv4(guest_mac: [u8; 6], packet: &[u8]) -> Response {
    let bad = |what: &str| Response::line(format!("bad ipv4 from the guest: {what}"));
    if let Some(report) = check_header(packet).or_else(|| forward(packet)) {
        return report;
    }
    match packet[9] {
        1 => {}
        17 => return crate::services::respond_udp(guest_mac, packet),
        // TCP needs the endpoint's state (`Peer::handle`).
        _ => return bad("protocol"),
    }
    let host: [u8; 4] = packet[16..20].try_into().unwrap_or_default();
    if packet[12..16] != GUEST_IP || !serves(&host) {
        return bad("addresses");
    }
    let icmp = &packet[20..];
    if icmp.len() < 8 || checksum(icmp) != 0 || icmp[1] != 0 {
        return bad("icmp");
    }
    let ident = u16::from_be_bytes([icmp[4], icmp[5]]);
    let seq = u16::from_be_bytes([icmp[6], icmp[7]]);
    let data = &icmp[8..];
    match icmp[0] {
        0 if ident == PEER_IDENT && data == PING_ME_DATA => Response::line(format!(
            "icmp echo reply from {} seq {seq} len {}: ok",
            ip(&GUEST_IP),
            data.len()
        )),
        0 if ident == BAD_IDENT => {
            Response::line(format!("unexpected reply to malformed frame {seq}"))
        }
        0 => bad("echo reply"),
        8 => respond_echo(guest_mac, host, ident, seq, data),
        _ => bad("icmp type"),
    }
}

/// Answers an echo request to `host` (the peer or the far host).
fn respond_echo(guest_mac: [u8; 6], host: [u8; 4], ident: u16, seq: u16, data: &[u8]) -> Response {
    let reply = ethernet(
        guest_mac,
        TYPE_IPV4,
        &ipv4(host, GUEST_IP, 1, &echo(0, ident, seq, data)),
    );
    let replied = format!(
        "icmp echo request{} seq {seq} len {}: replied",
        to(&host),
        data.len()
    );
    let mut response = Response::default();
    if data.starts_with(b"axiom:silent") {
        response.lines.push(format!(
            "icmp echo request seq {seq} len {}: silent",
            data.len()
        ));
        return response;
    }
    if data.starts_with(b"axiom:malformed") {
        let frames = malformed(guest_mac);
        response
            .lines
            .push(format!("malformed: {} frames", frames.len()));
        response.replies.extend(frames);
    }
    if data.starts_with(b"axiom:ping-me") {
        response.replies.push(ethernet(
            [0xff; 6],
            TYPE_ARP,
            &arp(1, (PEER_MAC, PEER_IP), ([0; 6], GUEST_IP)),
        ));
        let mut request = ethernet(
            guest_mac,
            TYPE_IPV4,
            &ipv4(PEER_IP, GUEST_IP, 1, &echo(8, PEER_IDENT, 1, PING_ME_DATA)),
        );
        // Link padding to the 60-byte minimum, which the guest ignores.
        request.resize(60, 0);
        response.replies.push(request);
        response
            .lines
            .push("ping-me: arp request and echo request sent".to_string());
    }
    response.replies.push(reply);
    response.lines.push(replied);
    if data.starts_with(b"axiom:quit") {
        response.lines.push("quit".to_string());
        response.quit = true;
    }
    response
}

/// One frame per defect the guest must drop, each otherwise a valid echo
/// request to it (identifier [`BAD_IDENT`], sequence 900 + its index), so
/// accepting one would draw a reply. The comment names the reason the
/// guest's counters must show.
pub fn malformed(guest_mac: [u8; 6]) -> Vec<Vec<u8>> {
    let icmp = |seq: u16| echo(8, BAD_IDENT, seq, b"malformed");
    let good = |seq: u16| ipv4(PEER_IP, GUEST_IP, 1, &icmp(seq));
    // Changes one header byte and fixes the checksum, so only that defect
    // shows.
    let with = |seq: u16, at: usize, value: u8| {
        let mut packet = good(seq);
        packet[at] = value;
        packet[10..12].copy_from_slice(&[0, 0]);
        let sum = checksum(&packet[..20]);
        packet[10..12].copy_from_slice(&sum.to_be_bytes());
        packet
    };
    let to_guest = |packet: &[u8]| ethernet(guest_mac, TYPE_IPV4, packet);
    let mut bad_header_checksum = good(905);
    bad_header_checksum[11] ^= 0xff;
    let mut bad_icmp_checksum = icmp(909);
    bad_icmp_checksum[3] ^= 0xff;
    let mut bad_arp = arp(1, (PEER_MAC, PEER_IP), ([0; 6], GUEST_IP));
    bad_arp[4] = 8;
    vec![
        // unsupported: IPv6
        ethernet(guest_mac, 0x86dd, &good(900)),
        // not-for-us: another MAC
        ethernet([2, 0, 0, 0, 0, 0x99], TYPE_IPV4, &good(901)),
        // truncated: 10 bytes of IPv4
        to_guest(&good(902)[..10]),
        // malformed: version 6
        to_guest(&with(903, 0, 0x65)),
        // malformed: header length 16
        to_guest(&with(904, 0, 0x44)),
        // checksum: IPv4 header
        to_guest(&bad_header_checksum),
        // length: total length beyond the frame
        to_guest(&with(906, 3, 200)),
        // fragment: more fragments
        to_guest(&with(907, 6, 0x20)),
        // fragment: offset 8
        to_guest(&with(908, 7, 0x01)),
        // checksum: ICMP
        to_guest(&ipv4(PEER_IP, GUEST_IP, 1, &bad_icmp_checksum)),
        // truncated: 4 bytes of ICMP
        to_guest(&ipv4(PEER_IP, GUEST_IP, 1, &icmp(910)[..4])),
        // malformed: ARP hardware length 8
        ethernet(guest_mac, TYPE_ARP, &bad_arp),
        // not-for-us: another IPv4 destination
        to_guest(&ipv4(PEER_IP, [10, 0, 2, 99], 1, &icmp(912))),
        // unsupported: an unassigned protocol
        to_guest(&ipv4(PEER_IP, GUEST_IP, 99, &icmp(913))),
    ]
}
