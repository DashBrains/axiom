//! The peer's IPv4 side (M20; ADR 0023): it is `10.0.2.2`, answers ARP
//! for that address and ICMP echo requests to it, and checks every IPv4
//! and ARP frame the guest sends. Echo data starting `axiom:` is a command
//! from the guest's test:
//! - `axiom:malformed`: first send [`malformed`]'s frames, each with one
//!   defect, then the reply;
//! - `axiom:ping-me`: first ask ARP for the guest's address and send it an
//!   echo request (padded to 60 bytes), then the reply;
//! - `axiom:silent`: no reply;
//! - `axiom:quit`: reply, then exit.
//!
//! Log lines the harness checks: `arp request for A from B: replied` (or
//! `: no answer`), `arp reply: A is at M`, `icmp echo request seq N len L:
//! replied`, `icmp echo reply from A seq N len L: ok`, `malformed: N
//! frames`. A guest frame that fails a check logs `bad …`, and a reply to
//! a malformed frame logs `unexpected …`; either fails the case.

use crate::PEER_MAC;

pub const PEER_IP: [u8; 4] = [10, 0, 2, 2];
pub const GUEST_IP: [u8; 4] = [10, 0, 2, 15];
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
        _ => respond_ipv4(guest_mac, payload),
    }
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
    if let Some(report) = check_header(packet) {
        return report;
    }
    match packet[9] {
        1 => {}
        17 => return crate::services::respond_udp(guest_mac, packet),
        // TCP needs the endpoint's state (`Peer::handle`).
        _ => return bad("protocol"),
    }
    if packet[12..16] != GUEST_IP || packet[16..20] != PEER_IP {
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
        8 => respond_echo(guest_mac, ident, seq, data),
        _ => bad("icmp type"),
    }
}

fn respond_echo(guest_mac: [u8; 6], ident: u16, seq: u16, data: &[u8]) -> Response {
    let reply = ethernet(
        guest_mac,
        TYPE_IPV4,
        &ipv4(PEER_IP, GUEST_IP, 1, &echo(0, ident, seq, data)),
    );
    let replied = format!("icmp echo request seq {seq} len {}: replied", data.len());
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
