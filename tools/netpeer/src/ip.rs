//! The peer's IPv4 side: it is `10.0.2.2`, answers ARP for that address and
//! ICMP echo requests to it, and checks every IPv4 and ARP frame the guest
//! sends.
//!
//! It is also the guest's router, with one host behind it, [`FAR_IP`]
//! (`192.0.2.80`), which answers ping, DNS, and TCP like the peer (with its
//! own address). The checks that the guest routes: every IPv4 frame goes to
//! the peer's MAC (the router's) unless it is the limited broadcast (`bad
//! ipv4 from the guest: to MAC M`); an on-link address other than the
//! peer's never reaches the router (`bad ipv4 from the guest: on-link A
//! sent to the router`); and the guest never asks ARP for an off-link
//! address (`bad arp from the guest: request for off-link A`). Packets for
//! any other off-link address are dropped, as a router without a route
//! would (`router: nothing at A, dropped`).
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
//! replied` (`icmp echo request to 192.0.2.80 seq N …` for the far host),
//! `icmp echo reply from A seq N len L: ok`, `malformed: N frames`. A guest
//! frame that fails a check logs `bad …`, and a reply to a malformed frame
//! logs `unexpected …`; either fails the case.

use std::fmt::Display;
use std::net::Ipv4Addr;

use crate::PEER_MAC;
use crate::services;
use crate::wire::{Reader, wire_u16};

pub(crate) const PEER_IP: [u8; 4] = [10, 0, 2, 2];
pub(crate) const GUEST_IP: [u8; 4] = [10, 0, 2, 15];
/// The host behind the peer's router (TEST-NET-1, RFC 5737).
pub(crate) const FAR_IP: [u8; 4] = [192, 0, 2, 80];
pub(crate) const TYPE_IPV4: u16 = 0x0800;
pub(crate) const TYPE_ARP: u16 = 0x0806;
/// Echo identifier of the peer's own requests (`ping-me`).
pub(crate) const PEER_IDENT: u16 = 0x7e57;
/// Echo identifier of the malformed frames: a reply to one is a failure.
pub(crate) const BAD_IDENT: u16 = 0xbad0;
pub(crate) const PROTOCOL_ICMP: u8 = 1;
pub(crate) const PROTOCOL_TCP: u8 = 6;
pub(crate) const PROTOCOL_UDP: u8 = 17;

const PING_ME_DATA: &[u8] = b"from the peer";
const LIMITED_BROADCAST: [u8; 4] = [255; 4];
const BROADCAST_MAC: [u8; 6] = [0xff; 6];
/// An ARP packet for IPv4 over Ethernet: hardware type, protocol type,
/// and the two address lengths.
const ARP_ETHERNET_IPV4: [u8; 6] = [0, 1, 8, 0, 6, 4];
const ARP_REQUEST: u16 = 1;
const ARP_REPLY: u16 = 2;
const ECHO_REPLY: u8 = 0;
const ECHO_REQUEST: u8 = 8;
/// The IPv4 header the peer writes and requires: no options.
const IPV4_VERSION_AND_LENGTH: u8 = 0x45;
const IPV4_HEADER_LEN: usize = 20;
/// "Don't fragment", as the guest sends everything.
const DONT_FRAGMENT: [u8; 2] = [0x40, 0];
/// The time to live of every packet on this link.
const TTL: u8 = 64;
/// The ethernet minimum frame, without its checksum.
const MIN_FRAME: usize = 60;

/// What one guest frame leads to.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Response {
    pub(crate) replies: Vec<Vec<u8>>,
    pub(crate) lines: Vec<String>,
    pub(crate) quit: bool,
    /// A frame of an EtherType the peer does not speak.
    pub(crate) other: bool,
}

impl Response {
    pub(crate) fn line(text: String) -> Self {
        Self {
            lines: vec![text],
            ..Self::default()
        }
    }

    /// A report that the guest's `protocol` message failed a check.
    pub(crate) fn bad(protocol: &str, what: impl Display) -> Self {
        Self::line(bad_line(protocol, what))
    }
}

/// The log line for a failed check of a guest's `protocol` message.
pub(crate) fn bad_line(protocol: &str, what: impl Display) -> String {
    format!("bad {protocol} from the guest: {what}")
}

/// The source and destination of an IPv4 packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Addresses {
    pub(crate) source: [u8; 4],
    pub(crate) destination: [u8; 4],
}

impl Addresses {
    /// From `host` (the peer or the far host) to the guest.
    pub(crate) fn to_guest(host: [u8; 4]) -> Self {
        Self {
            source: host,
            destination: GUEST_IP,
        }
    }

    /// The checksum of a TCP or UDP `segment` with its IPv4 pseudo-header
    /// (RFC 9293 3.1): zero when the segment's own checksum is right.
    pub(crate) fn transport_checksum(self, protocol: u8, segment: &[u8]) -> u16 {
        let mut pseudo = self.source.to_vec();
        pseudo.extend_from_slice(&self.destination);
        pseudo.extend_from_slice(&[0, protocol]);
        pseudo.extend_from_slice(&wire_u16(segment.len()).to_be_bytes());
        pseudo.extend_from_slice(segment);

        checksum(&pseudo)
    }
}

/// Whether the peer answers for `address`: itself, or the far host.
pub(crate) fn serves(address: [u8; 4]) -> bool {
    address == PEER_IP || address == FAR_IP
}

/// Whether `address` is on the guest's network, `10.0.2.0/24`.
pub(crate) fn on_link(address: [u8; 4]) -> bool {
    address[..3] == PEER_IP[..3]
}

/// What log lines add for the far host: `" to 192.0.2.80"`; nothing for
/// the peer, so its lines are unchanged.
pub(crate) fn to(host: [u8; 4]) -> String {
    if host == PEER_IP {
        return String::new();
    }

    format!(" to {}", ip_text(host))
}

pub(crate) fn ip_text(address: [u8; 4]) -> String {
    Ipv4Addr::from(address).to_string()
}

pub(crate) fn mac_text(address: &[u8]) -> String {
    address
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// The Internet checksum (RFC 1071): zero over a block whose own checksum
/// is right.
pub(crate) fn checksum(bytes: &[u8]) -> u16 {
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

    let [_, _, high, low] = sum.to_be_bytes();

    !u16::from_be_bytes([high, low])
}

/// A frame from the guest, split at its Ethernet header.
pub(crate) struct Ethernet<'a> {
    pub(crate) destination: [u8; 6],
    pub(crate) source: [u8; 6],
    pub(crate) ethertype: u16,
    pub(crate) payload: &'a [u8],
}

impl<'a> Ethernet<'a> {
    /// `None` for a frame too short for the header.
    pub(crate) fn parse(frame: &'a [u8]) -> Option<Self> {
        let mut reader = Reader::new(frame);

        Some(Self {
            destination: reader.array()?,
            source: reader.array()?,
            ethertype: reader.u16()?,
            payload: reader.rest(),
        })
    }

    /// Whether the payload is an IPv4 packet that carries TCP, which needs
    /// the endpoint's state to answer.
    pub(crate) fn carries_tcp(&self) -> bool {
        self.ethertype == TYPE_IPV4 && self.payload.get(9) == Some(&PROTOCOL_TCP)
    }
}

/// A frame from the peer to `destination`.
pub(crate) fn ethernet(destination: [u8; 6], ethertype: u16, payload: &[u8]) -> Vec<u8> {
    let mut out = destination.to_vec();
    out.extend_from_slice(&PEER_MAC);
    out.extend_from_slice(&ethertype.to_be_bytes());
    out.extend_from_slice(payload);

    out
}

pub(crate) fn arp(op: u16, sender: ([u8; 6], [u8; 4]), target: ([u8; 6], [u8; 4])) -> Vec<u8> {
    let mut out = ARP_ETHERNET_IPV4.to_vec();
    out.extend_from_slice(&op.to_be_bytes());
    out.extend_from_slice(&sender.0);
    out.extend_from_slice(&sender.1);
    out.extend_from_slice(&target.0);
    out.extend_from_slice(&target.1);

    out
}

/// An IPv4 packet with a correct header checksum.
pub(crate) fn ipv4(addresses: Addresses, protocol: u8, payload: &[u8]) -> Vec<u8> {
    let total = wire_u16(IPV4_HEADER_LEN + payload.len());
    let mut out = vec![IPV4_VERSION_AND_LENGTH, 0];
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(&[0, 1, 0, 0, TTL, protocol, 0, 0]);
    out.extend_from_slice(&addresses.source);
    out.extend_from_slice(&addresses.destination);

    let sum = checksum(&out);
    out[10..12].copy_from_slice(&sum.to_be_bytes());
    out.extend_from_slice(payload);

    out
}

/// An IPv4 packet as the guest sends it: [`ipv4`] with "don't fragment".
#[cfg(test)]
pub(crate) fn guest_ipv4(addresses: Addresses, protocol: u8, payload: &[u8]) -> Vec<u8> {
    let mut packet = ipv4(addresses, protocol, payload);
    packet[6..8].copy_from_slice(&DONT_FRAGMENT);
    packet[10..12].copy_from_slice(&[0, 0]);

    let sum = checksum(&packet[..IPV4_HEADER_LEN]);
    packet[10..12].copy_from_slice(&sum.to_be_bytes());

    packet
}

/// An IPv4 packet from the guest whose header passed the peer's checks.
pub(crate) struct Ipv4<'a> {
    pub(crate) addresses: Addresses,
    pub(crate) protocol: u8,
    pub(crate) payload: &'a [u8],
}

impl<'a> Ipv4<'a> {
    /// Parses and checks the header of a packet from the guest, then asks
    /// the router whether it goes anywhere.
    ///
    /// # Errors
    ///
    /// The report to log, when the header fails a check or the router
    /// drops or refuses the packet.
    pub(crate) fn from_guest(packet: &'a [u8]) -> Result<Self, Response> {
        let bad = |what| Response::bad("ipv4", what);
        let Some((header, payload)) = packet.split_first_chunk::<IPV4_HEADER_LEN>() else {
            return Err(bad("header"));
        };
        let [
            version,
            _,
            total_high,
            total_low,
            _,
            _,
            flags_high,
            flags_low,
            ttl,
            protocol,
            _,
            _,
            source_0,
            source_1,
            source_2,
            source_3,
            destination_0,
            destination_1,
            destination_2,
            destination_3,
        ] = *header;

        if version != IPV4_VERSION_AND_LENGTH {
            return Err(bad("header"));
        }
        if checksum(header) != 0 {
            return Err(bad("header checksum"));
        }
        if usize::from(u16::from_be_bytes([total_high, total_low])) != packet.len() {
            return Err(bad("total length"));
        }
        if [flags_high, flags_low] != DONT_FRAGMENT || ttl != TTL {
            return Err(bad("flags or ttl"));
        }

        let parsed = Self {
            addresses: Addresses {
                source: [source_0, source_1, source_2, source_3],
                destination: [destination_0, destination_1, destination_2, destination_3],
            },
            protocol,
            payload,
        };
        match parsed.unrouted() {
            Some(report) => Err(report),
            None => Ok(parsed),
        }
    }

    /// The router's part: `None` for a host the peer serves (or the
    /// limited broadcast), otherwise what becomes of the packet.
    fn unrouted(&self) -> Option<Response> {
        let destination = self.addresses.destination;
        if serves(destination) || destination == LIMITED_BROADCAST {
            return None;
        }
        if on_link(destination) {
            return Some(Response::bad(
                "ipv4",
                format!("on-link {} sent to the router", ip_text(destination)),
            ));
        }

        Some(Response::line(format!(
            "router: nothing at {}, dropped",
            ip_text(destination)
        )))
    }
}

/// An IPv4 frame from the guest goes to the peer's MAC (the only host on
/// the link, and the router), or to the broadcast MAC for the limited
/// broadcast (DHCP); `Some` with the report otherwise.
fn check_link(ethernet: &Ethernet<'_>) -> Option<Response> {
    let to_peer = ethernet.destination == PEER_MAC;
    let limited_broadcast = ethernet.destination == BROADCAST_MAC
        && ethernet.payload.get(16..20) == Some(&LIMITED_BROADCAST[..]);
    if to_peer || limited_broadcast {
        return None;
    }

    Some(Response::bad(
        "ipv4",
        format!("to MAC {}", mac_text(&ethernet.destination)),
    ))
}

/// The IPv4 packet in a frame from the guest, if the frame and the packet
/// pass the peer's checks.
///
/// # Errors
///
/// The report to log when a check fails.
pub(crate) fn accept<'a>(ethernet: &Ethernet<'a>) -> Result<Ipv4<'a>, Response> {
    if let Some(report) = check_link(ethernet) {
        return Err(report);
    }

    Ipv4::from_guest(ethernet.payload)
}

/// Handles one ARP or IPv4 frame from the guest.
pub(crate) fn respond(ethernet: &Ethernet<'_>) -> Response {
    if ethernet.ethertype == TYPE_ARP {
        return respond_arp(ethernet.source, ethernet.payload);
    }

    let packet = match accept(ethernet) {
        Ok(packet) => packet,
        Err(report) => return report,
    };

    match packet.protocol {
        PROTOCOL_ICMP => respond_icmp(ethernet.source, &packet),
        PROTOCOL_UDP => services::respond_udp(ethernet.source, &packet),
        // TCP needs the endpoint's state (`Peer::handle`).
        _ => Response::bad("ipv4", "protocol"),
    }
}

/// The fields of a guest's ARP packet.
struct Arp {
    operation: u16,
    sender_mac: [u8; 6],
    sender_ip: [u8; 4],
    target_mac: [u8; 6],
    target_ip: [u8; 4],
}

impl Arp {
    /// `None` unless `payload` holds an Ethernet/IPv4 ARP packet.
    fn parse(payload: &[u8]) -> Option<Self> {
        let mut reader = Reader::new(payload);
        if reader.array()? != ARP_ETHERNET_IPV4 {
            return None;
        }

        Some(Self {
            operation: reader.u16()?,
            sender_mac: reader.array()?,
            sender_ip: reader.array()?,
            target_mac: reader.array()?,
            target_ip: reader.array()?,
        })
    }
}

fn respond_arp(guest_mac: [u8; 6], payload: &[u8]) -> Response {
    let Some(request) = Arp::parse(payload) else {
        return Response::bad("arp", format!("{} bytes", payload.len()));
    };
    if request.sender_mac != guest_mac || request.sender_ip != GUEST_IP {
        return Response::bad(
            "arp",
            format!(
                "sender {} at {}",
                ip_text(request.sender_ip),
                mac_text(&request.sender_mac)
            ),
        );
    }

    let target = ip_text(request.target_ip);
    let sender = ip_text(request.sender_ip);
    match request.operation {
        ARP_REQUEST if !on_link(request.target_ip) => {
            Response::bad("arp", format!("request for off-link {target}"))
        }
        ARP_REQUEST if request.target_ip == PEER_IP => Response {
            replies: vec![ethernet(
                guest_mac,
                TYPE_ARP,
                &arp(ARP_REPLY, (PEER_MAC, PEER_IP), (guest_mac, GUEST_IP)),
            )],
            lines: vec![format!("arp request for {target} from {sender}: replied")],
            ..Response::default()
        },
        ARP_REQUEST => Response::line(format!("arp request for {target} from {sender}: no answer")),
        ARP_REPLY if request.target_ip == PEER_IP && request.target_mac == PEER_MAC => {
            Response::line(format!(
                "arp reply: {sender} is at {}",
                mac_text(&request.sender_mac)
            ))
        }
        operation => Response::bad("arp", format!("operation {operation}")),
    }
}

/// An ICMP echo message.
pub(crate) struct Echo<'a> {
    kind: u8,
    ident: u16,
    seq: u16,
    data: &'a [u8],
}

impl<'a> Echo<'a> {
    pub(crate) fn request(ident: u16, seq: u16, data: &'a [u8]) -> Self {
        Self {
            kind: ECHO_REQUEST,
            ident,
            seq,
            data,
        }
    }

    pub(crate) fn reply(ident: u16, seq: u16, data: &'a [u8]) -> Self {
        Self {
            kind: ECHO_REPLY,
            ident,
            seq,
            data,
        }
    }

    /// `None` unless `icmp` is a whole message with a right checksum and
    /// code 0.
    fn parse(icmp: &'a [u8]) -> Option<Self> {
        let (header, data) = icmp.split_first_chunk::<8>()?;
        let [kind, code, _, _, ident_high, ident_low, seq_high, seq_low] = *header;
        if checksum(icmp) != 0 || code != 0 {
            return None;
        }

        Some(Self {
            kind,
            ident: u16::from_be_bytes([ident_high, ident_low]),
            seq: u16::from_be_bytes([seq_high, seq_low]),
            data,
        })
    }

    /// The message with its checksum.
    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        let mut out = vec![self.kind, 0, 0, 0];
        out.extend_from_slice(&self.ident.to_be_bytes());
        out.extend_from_slice(&self.seq.to_be_bytes());
        out.extend_from_slice(self.data);

        let sum = checksum(&out);
        out[2..4].copy_from_slice(&sum.to_be_bytes());

        out
    }
}

fn respond_icmp(guest_mac: [u8; 6], packet: &Ipv4<'_>) -> Response {
    let host = packet.addresses.destination;
    if packet.addresses.source != GUEST_IP || !serves(host) {
        return Response::bad("ipv4", "addresses");
    }
    let Some(echo) = Echo::parse(packet.payload) else {
        return Response::bad("ipv4", "icmp");
    };

    match echo.kind {
        ECHO_REPLY if echo.ident == PEER_IDENT && echo.data == PING_ME_DATA => {
            Response::line(format!(
                "icmp echo reply from {} seq {} len {}: ok",
                ip_text(GUEST_IP),
                echo.seq,
                echo.data.len()
            ))
        }
        ECHO_REPLY if echo.ident == BAD_IDENT => {
            Response::line(format!("unexpected reply to malformed frame {}", echo.seq))
        }
        ECHO_REPLY => Response::bad("ipv4", "echo reply"),
        ECHO_REQUEST => respond_echo(guest_mac, host, &echo),
        _ => Response::bad("ipv4", "icmp type"),
    }
}

/// Answers an echo request to `host` (the peer or the far host).
fn respond_echo(guest_mac: [u8; 6], host: [u8; 4], request: &Echo<'_>) -> Response {
    let data = request.data;
    let mut response = Response::default();

    if data.starts_with(b"axiom:silent") {
        response.lines.push(format!(
            "icmp echo request seq {} len {}: silent",
            request.seq,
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
        response.replies.extend(ping_me(guest_mac));
        response
            .lines
            .push("ping-me: arp request and echo request sent".to_string());
    }

    let echoed = Echo::reply(request.ident, request.seq, data).to_bytes();
    response.replies.push(ethernet(
        guest_mac,
        TYPE_IPV4,
        &ipv4(Addresses::to_guest(host), PROTOCOL_ICMP, &echoed),
    ));
    response.lines.push(format!(
        "icmp echo request{} seq {} len {}: replied",
        to(host),
        request.seq,
        data.len()
    ));

    if data.starts_with(b"axiom:quit") {
        response.lines.push("quit".to_string());
        response.quit = true;
    }

    response
}

/// What `axiom:ping-me` sends before the reply: an ARP request for the
/// guest's address, and an echo request to it.
fn ping_me(guest_mac: [u8; 6]) -> [Vec<u8>; 2] {
    let arp_request = ethernet(
        BROADCAST_MAC,
        TYPE_ARP,
        &arp(ARP_REQUEST, (PEER_MAC, PEER_IP), ([0; 6], GUEST_IP)),
    );

    let echo = Echo::request(PEER_IDENT, 1, PING_ME_DATA).to_bytes();
    let mut echo_request = ethernet(
        guest_mac,
        TYPE_IPV4,
        &ipv4(Addresses::to_guest(PEER_IP), PROTOCOL_ICMP, &echo),
    );
    // Link padding to the 60-byte minimum, which the guest ignores.
    echo_request.resize(MIN_FRAME, 0);

    [arp_request, echo_request]
}

/// One frame per defect the guest must drop, each otherwise a valid echo
/// request to it (identifier [`BAD_IDENT`], sequence 900 + its index), so
/// accepting one would draw a reply. The comment names the reason the
/// guest's counters must show.
pub(crate) fn malformed(guest_mac: [u8; 6]) -> Vec<Vec<u8>> {
    let from_peer = Addresses::to_guest(PEER_IP);
    let icmp = |seq: u16| Echo::request(BAD_IDENT, seq, b"malformed").to_bytes();
    let good = |seq: u16| ipv4(from_peer, PROTOCOL_ICMP, &icmp(seq));
    // Changes one header byte and fixes the checksum, so only that defect
    // shows.
    let with = |seq: u16, at: usize, value: u8| {
        let mut packet = good(seq);
        packet[at] = value;
        packet[10..12].copy_from_slice(&[0, 0]);

        let sum = checksum(&packet[..IPV4_HEADER_LEN]);
        packet[10..12].copy_from_slice(&sum.to_be_bytes());

        packet
    };
    let to_guest = |packet: &[u8]| ethernet(guest_mac, TYPE_IPV4, packet);

    let mut bad_header_checksum = good(905);
    bad_header_checksum[11] ^= 0xff;
    let mut bad_icmp_checksum = icmp(909);
    bad_icmp_checksum[3] ^= 0xff;
    let mut bad_arp = arp(ARP_REQUEST, (PEER_MAC, PEER_IP), ([0; 6], GUEST_IP));
    bad_arp[4] = 8;
    let to_other_host = Addresses {
        source: PEER_IP,
        destination: [10, 0, 2, 99],
    };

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
        to_guest(&ipv4(from_peer, PROTOCOL_ICMP, &bad_icmp_checksum)),
        // truncated: 4 bytes of ICMP
        to_guest(&ipv4(from_peer, PROTOCOL_ICMP, &icmp(910)[..4])),
        // malformed: ARP hardware length 8
        ethernet(guest_mac, TYPE_ARP, &bad_arp),
        // not-for-us: another IPv4 destination
        to_guest(&ipv4(to_other_host, PROTOCOL_ICMP, &icmp(912))),
        // unsupported: an unassigned protocol
        to_guest(&ipv4(from_peer, 99, &icmp(913))),
    ]
}
